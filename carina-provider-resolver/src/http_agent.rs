use std::error::Error;
use std::time::Duration;
use std::{fmt, io};

use ureq::config::ConfigBuilder;
use ureq::typestate::AgentScope;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, DefaultConnector, NextTimeout, Transport,
};

// Allow ample time for DNS and TCP/TLS setup while bounding unreachable endpoints.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);
// Sixty seconds with zero bytes is far beyond a healthy GitHub/object-store
// transfer pause, but still bounds a dead connection. Total transfer time is
// unbounded so large provider assets can finish even over slow links.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone)]
#[expect(
    clippy::disallowed_types,
    reason = "only this module may hold the raw agent; callers cannot extract or rebuild its configuration"
)]
pub(crate) struct ProviderAgent(ureq::Agent);

impl ProviderAgent {
    pub(crate) fn get(&self, url: &str) -> ureq::RequestBuilder<ureq::typestate::WithoutBody> {
        self.0.get(url)
    }

    #[cfg(test)]
    pub(crate) fn timeouts(&self) -> ureq::config::Timeouts {
        self.0.config().timeouts()
    }

    #[cfg(test)]
    pub(crate) fn max_redirects(&self) -> u32 {
        self.0.config().max_redirects()
    }

    #[cfg(test)]
    pub(crate) fn https_only(&self) -> bool {
        self.0.config().https_only()
    }
}

pub(crate) fn provider_agent(
    configure: impl FnOnce(ConfigBuilder<AgentScope>) -> ConfigBuilder<AgentScope>,
) -> ProviderAgent {
    agent_with_timeouts(configure, CONNECT_TIMEOUT, RESOLVE_TIMEOUT, IDLE_TIMEOUT)
}

#[expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the single provider HTTP agent constructor installs connect, resolve, and per-read idle timeouts"
)]
fn agent_with_timeouts(
    configure: impl FnOnce(ConfigBuilder<AgentScope>) -> ConfigBuilder<AgentScope>,
    connect: Duration,
    resolve: Duration,
    idle: Duration,
) -> ProviderAgent {
    let config = configure(ureq::Agent::config_builder())
        // Apply these after caller policy so the bounds cannot be removed.
        .timeout_connect(Some(connect))
        .timeout_resolve(Some(resolve))
        // ureq receive timeouts are whole-phase deadlines, not inactivity
        // limits. Do not put a deadline on a progressing download.
        .timeout_global(None)
        .timeout_per_call(None)
        .timeout_recv_response(None)
        .timeout_recv_body(None)
        .build();
    ProviderAgent(ureq::Agent::with_parts(
        config,
        HostConnector {
            // Wrap LAST to retain all of ureq's proxy and TLS handling.
            inner: DefaultConnector::default().chain(IdleTimeoutConnector { idle }),
        },
        // ureq resolves before invoking the connector, including after redirects.
        HostResolver(DefaultResolver::default()),
    ))
}

#[cfg(test)]
pub(crate) fn test_provider_agent(
    configure: impl FnOnce(ConfigBuilder<AgentScope>) -> ConfigBuilder<AgentScope>,
    connect: Duration,
    resolve: Duration,
    idle: Duration,
) -> ProviderAgent {
    agent_with_timeouts(configure, connect, resolve, idle)
}

#[derive(Debug)]
struct HostResolver<R>(R);

impl<R: Resolver> Resolver for HostResolver<R> {
    #[expect(
        clippy::disallowed_types,
        reason = "ureq's Resolver trait requires the raw Config; it is only passed to the default resolver"
    )]
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        self.0
            .resolve(uri, config, timeout)
            .map_err(|error| with_host(uri.host(), error))
    }
}

#[derive(Debug)]
struct HostConnector<C> {
    inner: C,
}

impl<T: Transport, C: Connector<T>> Connector<T> for HostConnector<C> {
    type Out = HostTransport<C::Out>;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<T>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        self.inner
            .connect(details, chained)
            .map(|transport| {
                transport.map(|inner| HostTransport {
                    inner,
                    host: details.uri.host().map(str::to_owned),
                })
            })
            .map_err(|error| with_host(details.uri.host(), error))
    }
}

#[derive(Debug)]
struct HostTransport<T> {
    inner: T,
    host: Option<String>,
}

impl<T: Transport> Transport for HostTransport<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        // TLS negotiation is lazy, so its failures need the connected host too.
        self.inner
            .transmit_output(amount, timeout)
            .map_err(|error| with_host(self.host.as_deref(), error))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.inner
            .await_input(timeout)
            .map_err(|error| with_host(self.host.as_deref(), error))
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

#[derive(Debug)]
struct RequestHostError {
    host: String,
    error: ureq::Error,
}

impl fmt::Display for RequestHostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "HTTP transport error from {}", self.host)
    }
}

impl Error for RequestHostError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.error)
    }
}

fn with_host(host: Option<&str>, error: ureq::Error) -> ureq::Error {
    // ureq uses this timeout as a signal to send the body without 100-continue.
    if matches!(error, ureq::Error::Timeout(ureq::Timeout::Await100)) {
        return error;
    }
    let Some(host) = host else { return error };
    // ureq treats some I/O kinds specially when receiving a response (for
    // example, a reset after a complete response). Preserve those semantics.
    let kind = match &error {
        ureq::Error::Io(error) => Some(error.kind()),
        _ => None,
    };
    let error = RequestHostError {
        host: host.to_owned(),
        error,
    };
    match kind {
        Some(kind) => ureq::Error::Io(io::Error::new(kind, error)),
        None => ureq::Error::Other(Box::new(error)),
    }
}

#[derive(Debug)]
struct IdleTimeoutConnector {
    idle: Duration,
}

impl<T: Transport> Connector<T> for IdleTimeoutConnector {
    type Out = IdleTimeoutTransport<T>;

    fn connect(
        &self,
        _: &ConnectionDetails<'_>,
        chained: Option<T>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| IdleTimeoutTransport {
            inner,
            idle: self.idle,
        }))
    }
}

#[derive(Debug)]
struct IdleTimeoutTransport<T> {
    inner: T,
    idle: Duration,
}

impl<T: Transport> Transport for IdleTimeoutTransport<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        // The lazy TLS handshake runs here during SendRequest. ureq's
        // next_timeout(SendRequest) still includes the connect deadline,
        // so a stalled handshake is bounded before response reads begin.
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, mut timeout: NextTimeout) -> Result<bool, ureq::Error> {
        // Preserve both the 100-continue deadline and ureq's send-body signal.
        if timeout.reason == ureq::Timeout::Await100 {
            return self.inner.await_input(timeout);
        }
        let idle = self.idle.into();
        let idle_is_next = idle <= timeout.after;
        // The underlying TCP transport sets a socket read timeout for each
        // read. A successful read therefore starts a fresh inactivity window.
        timeout.after = timeout.after.min(idle);
        self.inner.await_input(timeout).map_err(|error| {
            let timed_out = matches!(error, ureq::Error::Timeout(reason) if reason != ureq::Timeout::Await100)
                || matches!(&error, ureq::Error::Io(error)
                    if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock));
            if idle_is_next && timed_out {
                // Preserve the actual limit through ureq's body-reader io::Error
                // conversion, including short limits used by loopback tests.
                ureq::Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    IdleTimeout {
                        idle: self.idle,
                    },
                ))
            } else {
                error
            }
        })
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

#[derive(Debug)]
struct IdleTimeout {
    idle: Duration,
}

impl fmt::Display for IdleTimeout {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "no data received for {:?}", self.idle)
    }
}

impl Error for IdleTimeout {}

pub(crate) fn url_host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown host".into())
}

/// Render transport failures without exposing paths, signed queries, userinfo,
/// or error payloads that may themselves contain a sensitive URL.
pub(crate) fn transport_error(url: &str, error: &(dyn Error + 'static)) -> String {
    render_transport_error(&url_host(url), error)
}

fn render_transport_error(host: &str, error: &(dyn Error + 'static)) -> String {
    if let Some(error) = error.downcast_ref::<RequestHostError>() {
        return render_transport_error(&error.host, &error.error);
    }
    if let Some(idle) = error.downcast_ref::<IdleTimeout>() {
        return format!("no data received from {host} for {:?}", idle.idle);
    }
    if let Some(tls) = error.downcast_ref::<rustls::Error>() {
        return format!("request to {host} failed: TLS negotiation failed: {tls}");
    }
    let detail = if let Some(error) = error.downcast_ref::<ureq::Error>() {
        match error {
            ureq::Error::Io(error) => return render_transport_error(host, error),
            ureq::Error::Other(error) => return render_transport_error(host, error.as_ref()),
            ureq::Error::Timeout(ureq::Timeout::RecvResponse | ureq::Timeout::RecvBody) => {
                return render_transport_error(host, &IdleTimeout { idle: IDLE_TIMEOUT });
            }
            ureq::Error::Timeout(reason) => {
                return format!("request to {host} timed out ({reason})");
            }
            ureq::Error::StatusCode(status) => format!("HTTP {status}"),
            ureq::Error::HostNotFound => "host not found".into(),
            ureq::Error::BadUri(_) => "invalid request URL".into(),
            ureq::Error::RequireHttpsOnly(_) => "HTTPS is required".into(),
            ureq::Error::Protocol(_) => "invalid HTTP response".into(),
            // Certificate and handshake diagnostics do not contain request URLs.
            ureq::Error::Tls(detail) => format!("TLS negotiation failed: {detail}"),
            ureq::Error::Rustls(detail) => return render_transport_error(host, detail),
            ureq::Error::TooManyRedirects => "too many redirects".into(),
            ureq::Error::RedirectFailed => "redirect failed".into(),
            ureq::Error::InvalidProxyUrl => "invalid proxy URL".into(),
            ureq::Error::ConnectionFailed => "connection failed".into(),
            ureq::Error::ConnectProxyFailed(reason) => format!("proxy CONNECT failed: {reason}"),
            ureq::Error::BodyExceedsLimit(limit) => format!("response body exceeds {limit} bytes"),
            ureq::Error::BodyStalled => "response body stopped making progress".into(),
            _ => "HTTP transport error".into(),
        }
    } else if let Some(error) = error.downcast_ref::<io::Error>() {
        if let Some(inner) = error.get_ref()
            && (inner.is::<RequestHostError>()
                || inner.is::<IdleTimeout>()
                || inner.is::<ureq::Error>()
                || inner.is::<io::Error>()
                || inner.is::<rustls::Error>())
        {
            return render_transport_error(host, inner);
        }
        if matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            return format!("request to {host} timed out");
        }
        error.kind().to_string()
    } else {
        "HTTP transport error".into()
    };
    format!("request to {host} failed: {detail}")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use carina_core::test_utils::loopback::LoopbackListener;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{self, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::Instant;

    pub(crate) const IDLE: Duration = Duration::from_millis(300);
    const CONNECT: Duration = Duration::from_secs(2);
    const BODY: [u8; 1024] = [b'x'; 1024];

    #[derive(Clone, Copy)]
    pub(crate) enum Response {
        NoHeaders,
        NoBody,
        PartialBody,
        SlowBody,
    }

    pub(crate) struct Server {
        pub(crate) url: String,
        stop: Sender<()>,
        thread: Option<JoinHandle<()>>,
    }

    impl Server {
        pub(crate) fn start(response: Response) -> Self {
            Self::spawn(response, None)
        }

        fn redirect_to(location: String) -> Self {
            Self::spawn(Response::NoHeaders, Some(location))
        }

        fn spawn(response: Response, redirect: Option<String>) -> Self {
            let listener = LoopbackListener::bind().unwrap();
            let address = listener.local_addr().unwrap();
            let (stop, stopped) = mpsc::channel();
            let thread = thread::spawn(move || {
                let mut stream = match listener.accept_within(Duration::from_secs(5)) {
                    Ok(stream) => stream,
                    Err(error) if error.kind() == io::ErrorKind::TimedOut => return,
                    Err(error) => panic!("loopback accept failed: {error}"),
                };
                stream.set_read_timeout(Some(CONNECT)).unwrap();
                stream.set_write_timeout(Some(CONNECT)).unwrap();
                stream.set_nodelay(true).unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                    let mut byte = [0];
                    match stream.read(&mut byte) {
                        Ok(1) => request.push(byte[0]),
                        Ok(_) => return,
                        Err(error) => panic!("loopback request read failed: {error}"),
                    }
                }
                if let Some(location) = redirect {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    return;
                }
                if !matches!(response, Response::NoHeaders)
                    && write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        BODY.len()
                    )
                    .is_err()
                {
                    return;
                }
                match response {
                    Response::SlowBody => {
                        for chunk in BODY.chunks(32) {
                            // wall-clock-ok: pace a real socket transfer while allowing prompt server shutdown.
                            if stopped.recv_timeout(IDLE / 6).is_ok()
                                || stream.write_all(chunk).is_err()
                            {
                                return;
                            }
                        }
                    }
                    Response::PartialBody => {
                        if stream.write_all(&BODY[..BODY.len() / 2]).is_err() {
                            return;
                        }
                        // wall-clock-ok: bound the stalled server even when the client has no idle timeout.
                        let _ = stopped.recv_timeout(Duration::from_secs(6));
                    }
                    Response::NoHeaders | Response::NoBody => {
                        // Also bounds a red run against the original agent with no timeouts.
                        // wall-clock-ok: bound the stalled server even when the client has no idle timeout.
                        let _ = stopped.recv_timeout(Duration::from_secs(6));
                    }
                }
            });
            Self {
                url: format!("http://{address}/private-provider.wasm?token=secret"),
                stop,
                thread: Some(thread),
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.stop.send(());
            let result = self.thread.take().unwrap().join();
            if !thread::panicking() {
                result.unwrap();
            }
        }
    }

    pub(crate) fn agent() -> ProviderAgent {
        test_provider_agent(|config| config.proxy(None), CONNECT, CONNECT, IDLE)
    }

    pub(crate) fn assert_idle_error(error: &str, elapsed: Duration) {
        assert_idle_error_from(error, elapsed, "127.0.0.1");
    }

    fn assert_idle_error_from(error: &str, elapsed: Duration, host: &str) {
        // wall-clock-ok: prove a stalled real socket read returns before the server's six-second fallback.
        assert!(
            elapsed < Duration::from_secs(5),
            "request took {elapsed:?}: {error}"
        );
        assert_eq!(error, format!("no data received from {host} for 300ms"));
    }

    fn download(agent: &ProviderAgent, url: &str) -> Result<Vec<u8>, String> {
        let response = agent
            .get(url)
            .call()
            .map_err(|error| transport_error(url, &error))?;
        let mut bytes = Vec::new();
        response
            .into_body()
            .into_reader()
            .read_to_end(&mut bytes)
            .map_err(|error| transport_error(url, &error))?;
        Ok(bytes)
    }

    fn assert_stalled(response: Response) {
        let server = Server::start(response);
        let started = Instant::now();
        let error = download(&agent(), &server.url).unwrap_err();
        assert_idle_error(&error, started.elapsed());
    }

    #[test]
    fn server_waits_for_a_request_sent_after_connect() {
        let server = Server::start(Response::NoBody);
        let url = url::Url::parse(&server.url).unwrap();
        let mut stream =
            std::net::TcpStream::connect((url.host_str().unwrap(), url.port().unwrap())).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut byte = [0];
        // wall-clock-ok: verify a real idle socket stays open before sending a request.
        let result = stream.read(&mut byte);
        assert!(
            matches!(
                &result,
                Err(error) if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                )
            ),
            "server should wait for a request after connect, got {result:?}"
        );

        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut response = [0; b"HTTP/1.1 200 OK\r\n".len()];
        // wall-clock-ok: bound the response read from the real loopback server.
        stream.read_exact(&mut response).unwrap();
        assert!(response.starts_with(b"HTTP/1.1 200 OK"));
    }

    #[test]
    fn provider_agent_times_out_before_headers() {
        assert_stalled(Response::NoHeaders);
    }

    #[test]
    fn provider_agent_times_out_before_body() {
        assert_stalled(Response::NoBody);
    }

    #[test]
    fn provider_agent_times_out_mid_body() {
        assert_stalled(Response::PartialBody);
    }

    #[test]
    fn provider_agent_redirect_stall_names_connected_host() {
        let target = Server::start(Response::PartialBody);
        let target_url = target.url.replacen("127.0.0.1", "localhost", 1);
        let redirect = Server::redirect_to(target_url);
        let started = Instant::now();
        let error = download(&agent(), &redirect.url).unwrap_err();
        assert_idle_error_from(&error, started.elapsed(), "localhost");
    }

    #[test]
    fn provider_agent_redirect_connection_failure_names_destination_host() {
        // Reserve the destination while A binds, so A cannot reuse its port.
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = target.local_addr().unwrap().port();
        let redirect = Server::redirect_to(format!(
            "http://localhost:{port}/private-provider.wasm?token=secret"
        ));
        drop(target);
        let error = download(&agent(), &redirect.url).unwrap_err();
        assert_eq!(error, "request to localhost failed: connection refused");
    }

    #[test]
    fn transport_errors_use_connected_host_and_request_host_fallback() {
        let url = "https://user:password@api.github.com/private-provider?token=secret";
        for (host, expected) in [
            (Some("objects.example.test"), "objects.example.test"),
            (None, "api.github.com"),
        ] {
            let mut transport = HostTransport {
                inner: IdleTimeoutTransport {
                    inner: FailingTransport::new(Failure::Timeout(ureq::Timeout::RecvBody)),
                    idle: IDLE,
                },
                host: host.map(str::to_owned),
            };
            let error = transport
                .await_input(NextTimeout {
                    after: CONNECT.into(),
                    reason: ureq::Timeout::RecvBody,
                })
                .unwrap_err();
            assert_eq!(
                transport_error(url, &error),
                format!("no data received from {expected} for 300ms")
            );
            assert_eq!(
                transport_error(url, &error.into_io()),
                format!("no data received from {expected} for 300ms")
            );
        }
    }

    #[test]
    fn provider_agent_allows_slow_progress() {
        let server = Server::start(Response::SlowBody);
        let started = Instant::now();
        assert_eq!(download(&agent(), &server.url).unwrap(), BODY);
        // wall-clock-ok: the real transfer must outlive four idle windows to rule out a whole-body deadline.
        assert!(started.elapsed() > IDLE * 4);
    }

    #[test]
    fn provider_agent_overrides_timeout_policy() {
        let server = Server::start(Response::SlowBody);
        let agent = test_provider_agent(
            |config| {
                config
                    .proxy(None)
                    .timeout_connect(None)
                    .timeout_resolve(None)
                    .timeout_global(Some(IDLE))
                    .timeout_per_call(Some(IDLE))
                    .timeout_recv_body(Some(IDLE))
            },
            CONNECT,
            CONNECT,
            IDLE,
        );
        assert_eq!(agent.timeouts().connect, Some(CONNECT));
        assert_eq!(agent.timeouts().resolve, Some(CONNECT));
        assert_eq!(download(&agent, &server.url).unwrap(), BODY);
    }

    #[test]
    fn provider_policy_cannot_remove_timeouts() {
        let agent = provider_agent(|config| {
            config
                .timeout_connect(None)
                .timeout_resolve(None)
                .timeout_global(Some(IDLE))
                .timeout_per_call(Some(IDLE))
                .timeout_recv_response(Some(IDLE))
                .timeout_recv_body(Some(IDLE))
        });
        let timeouts = agent.timeouts();
        assert_eq!(timeouts.connect, Some(CONNECT_TIMEOUT));
        assert_eq!(timeouts.resolve, Some(RESOLVE_TIMEOUT));
        assert_eq!(timeouts.global, None);
        assert_eq!(timeouts.per_call, None);
        assert_eq!(timeouts.recv_response, None);
        assert_eq!(timeouts.recv_body, None);
    }

    #[test]
    fn transport_errors_keep_tls_details_without_exposing_request_url() {
        let url = "https://user:password@api.github.com/private-provider?token=secret";
        for (error, detail) in [
            (
                ureq::Error::Tls("certificate issuer is unknown"),
                "certificate issuer is unknown",
            ),
            (
                ureq::Error::Rustls(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::UnknownIssuer,
                )),
                "invalid peer certificate: UnknownIssuer",
            ),
            (
                ureq::Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
                )),
                "invalid peer certificate: UnknownIssuer",
            ),
        ] {
            let expected =
                format!("request to api.github.com failed: TLS negotiation failed: {detail}");
            assert_eq!(transport_error(url, &error), expected);
            assert_eq!(transport_error(url, &io::Error::other(error)), expected);
        }
    }

    #[test]
    fn transport_errors_keep_proxy_connect_reason() {
        let error = ureq::Error::ConnectProxyFailed("proxy authentication required".into());
        let url = "https://user:password@api.github.com/private-provider?token=secret";
        assert_eq!(
            transport_error(url, &error),
            "request to api.github.com failed: proxy CONNECT failed: proxy authentication required"
        );
        assert_eq!(
            transport_error(url, &io::Error::other(error)),
            "request to api.github.com failed: proxy CONNECT failed: proxy authentication required"
        );
    }

    #[test]
    fn transport_timeouts_report_their_phase_without_claiming_receive_inactivity() {
        let url = "https://user:password@api.github.com/private-provider?token=secret";
        for reason in [
            ureq::Timeout::Global,
            ureq::Timeout::PerCall,
            ureq::Timeout::Resolve,
            ureq::Timeout::Connect,
            ureq::Timeout::SendRequest,
            ureq::Timeout::SendBody,
            ureq::Timeout::Await100,
        ] {
            assert_eq!(
                transport_error(url, &ureq::Error::Timeout(reason)),
                format!("request to api.github.com timed out ({reason})")
            );
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum Failure {
        Timeout(ureq::Timeout),
        HostNotFound,
        Refused,
        Certificate,
    }

    impl Failure {
        fn error(self) -> ureq::Error {
            match self {
                Self::Timeout(reason) => ureq::Error::Timeout(reason),
                Self::HostNotFound => ureq::Error::HostNotFound,
                Self::Refused => ureq::Error::Io(io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    "http://user:password@objects.example.test/private?token=secret",
                )),
                Self::Certificate => ureq::Error::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer),
                )),
            }
        }
    }

    impl Connector for Failure {
        type Out = FailingTransport;

        fn connect(
            &self,
            _: &ConnectionDetails<'_>,
            _: Option<()>,
        ) -> Result<Option<Self::Out>, ureq::Error> {
            Err(self.error())
        }
    }

    impl Resolver for Failure {
        #[expect(
            clippy::disallowed_types,
            reason = "the resolver test double must implement ureq's raw Config signature inside http_agent"
        )]
        fn resolve(
            &self,
            _: &ureq::http::Uri,
            _: &ureq::config::Config,
            _: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, ureq::Error> {
            Err(self.error())
        }
    }

    #[derive(Debug)]
    struct FailingTransport {
        buffers: ureq::unversioned::transport::LazyBuffers,
        received: Option<NextTimeout>,
        failure: Failure,
    }

    impl FailingTransport {
        fn new(failure: Failure) -> Self {
            Self {
                buffers: ureq::unversioned::transport::LazyBuffers::new(8, 8),
                received: None,
                failure,
            }
        }
    }

    impl Transport for FailingTransport {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }
        fn transmit_output(&mut self, _: usize, _: NextTimeout) -> Result<(), ureq::Error> {
            Err(self.failure.error())
        }
        fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
            self.received = Some(timeout);
            Err(self.failure.error())
        }
        fn is_open(&mut self) -> bool {
            true
        }
    }

    #[test]
    fn host_wrappers_preserve_destination_for_dns_connect_and_tls_errors() {
        use ureq::unversioned::transport::time::Instant as TransportInstant;

        let agent = agent();
        let uri = "https://objects.example.test/private?token=secret"
            .parse()
            .unwrap();
        let resolver = DefaultResolver::default();
        let timeout = NextTimeout {
            after: CONNECT.into(),
            reason: ureq::Timeout::Connect,
        };
        let details = ConnectionDetails {
            uri: &uri,
            addrs: resolver.empty(),
            config: agent.0.config(),
            request_level: false,
            resolver: &resolver,
            now: TransportInstant::now(),
            timeout,
            current_time: std::sync::Arc::new(TransportInstant::now),
            run_connector: std::sync::Arc::new(|_| unreachable!("the test connector only fails")),
        };
        let assert_host = |error: ureq::Error, expected: &str| {
            let request = "https://user:password@api.github.com/private?token=secret";
            assert_eq!(transport_error(request, &error), expected);
            assert_eq!(transport_error(request, &io::Error::other(error)), expected);
        };
        for (failure, detail) in [
            (
                Failure::Timeout(ureq::Timeout::Connect),
                "timed out (connect)",
            ),
            (
                Failure::Timeout(ureq::Timeout::Resolve),
                "timed out (resolve)",
            ),
            (Failure::HostNotFound, "failed: host not found"),
            (Failure::Refused, "failed: connection refused"),
            (
                Failure::Certificate,
                "failed: TLS negotiation failed: invalid peer certificate: UnknownIssuer",
            ),
        ] {
            let expected = format!("request to objects.example.test {detail}");
            let connector = HostConnector { inner: failure };
            assert_host(connector.connect(&details, None).unwrap_err(), &expected);
            let resolver = HostResolver(failure);
            assert_host(
                resolver
                    .resolve(&uri, agent.0.config(), timeout)
                    .unwrap_err(),
                &expected,
            );
            let mut transport = HostTransport {
                inner: FailingTransport::new(failure),
                host: Some("objects.example.test".into()),
            };
            // Lazy TLS errors occur on transmit, not just when connecting.
            assert_host(
                transport.transmit_output(0, timeout).unwrap_err(),
                &expected,
            );
            assert_host(transport.await_input(timeout).unwrap_err(), &expected);
        }
    }

    #[test]
    fn host_wrapper_preserves_io_kinds_for_http_response_handling() {
        for kind in [
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::InvalidData,
        ] {
            let error = with_host(
                Some("objects.example.test"),
                ureq::Error::Io(io::Error::new(kind, "private error payload")),
            );
            assert!(matches!(&error, ureq::Error::Io(error) if error.kind() == kind));
            assert_eq!(error.into_io().kind(), kind);
        }
    }

    #[test]
    fn idle_transport_preserves_await100_timeout_and_deadline() {
        let mut transport = HostTransport {
            inner: IdleTimeoutTransport {
                inner: FailingTransport::new(Failure::Timeout(ureq::Timeout::Await100)),
                idle: IDLE,
            },
            host: Some("objects.example.test".into()),
        };
        let timeout = NextTimeout {
            after: Duration::from_secs(2).into(),
            reason: ureq::Timeout::Await100,
        };
        let error = transport.await_input(timeout).unwrap_err();
        assert!(
            matches!(error, ureq::Error::Timeout(ureq::Timeout::Await100)),
            "{error:?}"
        );
        assert_eq!(transport.inner.inner.received, Some(timeout));
    }

    #[test]
    fn transport_errors_only_expose_host() {
        let url = "https://user:password@api.github.com/private-provider?token=secret";
        let errors: Vec<Box<dyn std::error::Error>> = vec![
            Box::new(ureq::Error::Timeout(ureq::Timeout::RecvResponse)),
            Box::new(std::io::Error::other(ureq::Error::Timeout(
                ureq::Timeout::RecvBody,
            ))),
        ];
        for error in errors {
            assert_eq!(
                transport_error(url, error.as_ref()),
                "no data received from api.github.com for 60s"
            );
        }
        for error in [
            ureq::Error::BadUri(url.into()),
            ureq::Error::RequireHttpsOnly(url.into()),
            ureq::Error::Io(std::io::Error::other(url.to_string())),
            ureq::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                url.to_string(),
            )),
        ] {
            let message = transport_error(url, &error);
            assert!(message.contains("api.github.com"), "{message}");
            for secret in [
                "user",
                "password",
                "private-provider",
                "token",
                "secret",
                "https://",
            ] {
                assert!(!message.contains(secret), "{message}");
            }
        }
        assert_eq!(
            transport_error(
                url,
                &io::Error::new(io::ErrorKind::TimedOut, url.to_string())
            ),
            "request to api.github.com timed out"
        );
    }
}
