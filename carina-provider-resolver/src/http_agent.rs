use std::error::Error;
use std::time::Duration;
use std::{fmt, io};

use ureq::config::ConfigBuilder;
use ureq::typestate::AgentScope;
use ureq::unversioned::resolver::DefaultResolver;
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

pub(crate) fn provider_agent(
    configure: impl FnOnce(ConfigBuilder<AgentScope>) -> ConfigBuilder<AgentScope>,
) -> ureq::Agent {
    agent_with_timeouts(configure, CONNECT_TIMEOUT, RESOLVE_TIMEOUT, IDLE_TIMEOUT)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the single provider HTTP agent constructor installs connect, resolve, and per-read idle timeouts"
)]
fn agent_with_timeouts(
    configure: impl FnOnce(ConfigBuilder<AgentScope>) -> ConfigBuilder<AgentScope>,
    connect: Duration,
    resolve: Duration,
    idle: Duration,
) -> ureq::Agent {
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
    ureq::Agent::with_parts(
        config,
        // Wrap LAST to retain all of ureq's proxy and TLS handling.
        DefaultConnector::default().chain(IdleTimeoutConnector { idle }),
        DefaultResolver::default(),
    )
}

#[cfg(test)]
pub(crate) fn test_provider_agent(
    configure: impl FnOnce(ConfigBuilder<AgentScope>) -> ConfigBuilder<AgentScope>,
    connect: Duration,
    resolve: Duration,
    idle: Duration,
) -> ureq::Agent {
    agent_with_timeouts(configure, connect, resolve, idle)
}

#[derive(Debug)]
struct IdleTimeoutConnector {
    idle: Duration,
}

impl<T: Transport> Connector<T> for IdleTimeoutConnector {
    type Out = IdleTimeoutTransport<T>;

    fn connect(
        &self,
        details: &ConnectionDetails<'_>,
        chained: Option<T>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| IdleTimeoutTransport {
            inner,
            idle: self.idle,
            host: details.uri.host().map(str::to_owned),
        }))
    }
}

#[derive(Debug)]
struct IdleTimeoutTransport<T> {
    inner: T,
    idle: Duration,
    host: Option<String>,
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
        let idle = self.idle.into();
        let idle_is_next = idle <= timeout.after;
        // The underlying TCP transport sets a socket read timeout for each
        // read. A successful read therefore starts a fresh inactivity window.
        timeout.after = timeout.after.min(idle);
        self.inner.await_input(timeout).map_err(|error| {
            let timed_out = matches!(error, ureq::Error::Timeout(_))
                || matches!(&error, ureq::Error::Io(error)
                    if matches!(error.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock));
            if idle_is_next && timed_out {
                // Preserve the actual limit through ureq's body-reader io::Error
                // conversion, including short limits used by loopback tests.
                ureq::Error::Io(io::Error::new(
                    io::ErrorKind::TimedOut,
                    IdleTimeout {
                        idle: self.idle,
                        host: self.host.clone(),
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
    host: Option<String>,
}

impl fmt::Display for IdleTimeout {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(host) = &self.host {
            write!(
                formatter,
                "no data received from {host} for {:?}",
                self.idle
            )
        } else {
            write!(formatter, "no data received for {:?}", self.idle)
        }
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
    let host = url_host(url);
    if let Some(idle) = error.downcast_ref::<IdleTimeout>() {
        let host = idle.host.as_deref().unwrap_or(&host);
        return format!("no data received from {host} for {:?}", idle.idle);
    }
    if let Some(tls) = error.downcast_ref::<rustls::Error>() {
        return format!("request to {host} failed: TLS negotiation failed: {tls}");
    }
    let detail = if let Some(error) = error.downcast_ref::<ureq::Error>() {
        match error {
            ureq::Error::Io(error) => return transport_error(url, error),
            ureq::Error::Other(error) => return transport_error(url, error.as_ref()),
            ureq::Error::Timeout(ureq::Timeout::Connect) => "connection timed out".into(),
            ureq::Error::Timeout(ureq::Timeout::Resolve) => "hostname resolution timed out".into(),
            ureq::Error::Timeout(_) => {
                return transport_error(
                    url,
                    &IdleTimeout {
                        idle: IDLE_TIMEOUT,
                        host: None,
                    },
                );
            }
            ureq::Error::StatusCode(status) => format!("HTTP {status}"),
            ureq::Error::HostNotFound => "host not found".into(),
            ureq::Error::BadUri(_) => "invalid request URL".into(),
            ureq::Error::RequireHttpsOnly(_) => "HTTPS is required".into(),
            ureq::Error::Protocol(_) => "invalid HTTP response".into(),
            // Certificate and handshake diagnostics do not contain request URLs.
            ureq::Error::Tls(detail) => format!("TLS negotiation failed: {detail}"),
            ureq::Error::Rustls(detail) => return transport_error(url, detail),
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
            && (inner.is::<IdleTimeout>()
                || inner.is::<ureq::Error>()
                || inner.is::<io::Error>()
                || inner.is::<rustls::Error>())
        {
            return transport_error(url, inner);
        }
        if matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            return transport_error(
                url,
                &IdleTimeout {
                    idle: IDLE_TIMEOUT,
                    host: None,
                },
            );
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
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            listener.set_nonblocking(true).unwrap();
            let (stop, stopped) = mpsc::channel();
            let thread = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            // wall-clock-ok: bound the real loopback listener if the client never connects.
                            if Instant::now() >= deadline
                                || stopped.recv_timeout(Duration::from_millis(5)).is_ok()
                            {
                                return;
                            }
                        }
                        Err(error) => panic!("loopback accept failed: {error}"),
                    }
                };
                stream.set_read_timeout(Some(CONNECT)).unwrap();
                stream.set_write_timeout(Some(CONNECT)).unwrap();
                stream.set_nodelay(true).unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
                    let mut byte = [0];
                    match stream.read(&mut byte) {
                        Ok(1) => request.push(byte[0]),
                        _ => return,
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

    pub(crate) fn agent() -> ureq::Agent {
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

    fn download(agent: &ureq::Agent, url: &str) -> Result<Vec<u8>, String> {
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
    fn transport_errors_use_connected_host_and_request_host_fallback() {
        let url = "https://user:password@api.github.com/private-provider?token=secret";
        for (host, expected) in [
            (Some("objects.example.test"), "objects.example.test"),
            (None, "api.github.com"),
        ] {
            let error = ureq::Error::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                IdleTimeout {
                    idle: IDLE,
                    host: host.map(str::to_owned),
                },
            ));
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
        assert_eq!(agent.config().timeouts().connect, Some(CONNECT));
        assert_eq!(agent.config().timeouts().resolve, Some(CONNECT));
        assert_eq!(download(&agent, &server.url).unwrap(), BODY);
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
    fn transport_errors_only_expose_host() {
        let url = "https://user:password@api.github.com/private-provider?token=secret";
        let errors: Vec<Box<dyn std::error::Error>> = vec![
            Box::new(ureq::Error::Timeout(ureq::Timeout::RecvResponse)),
            Box::new(std::io::Error::other(ureq::Error::Timeout(
                ureq::Timeout::RecvBody,
            ))),
            Box::new(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                url.to_string(),
            )),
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
    }
}
